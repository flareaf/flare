//! `OutboxStore` on SQLite (docs/guidelines/cells.md C9, C10, C11).
//!
//! A peer's heads are read through `outbox_by_group`, one group after the
//! next, never by a scan of the table. Every delete of a row goes through
//! `held::delete_rows_tx`, so what the outbox counts as held stays true.

use std::sync::PoisonError;

use async_trait::async_trait;
use rusqlite::{OptionalExtension, params};

use super::held::delete_rows_tx;
use super::{Applied, OutboxRow, OutboxStore, apply};
use crate::address::DeviceId;
use crate::store::{SqliteStore, StoreResult};

#[async_trait]
impl OutboxStore for SqliteStore {
    async fn outbox_hosts(&self) -> StoreResult<Vec<String>> {
        self.read(|conn| {
            let sql = "WITH RECURSIVE h(host) AS (SELECT MIN(peer_host) FROM outbox \
                       UNION ALL SELECT (SELECT MIN(peer_host) FROM outbox \
                       WHERE peer_host > h.host) FROM h WHERE h.host IS NOT NULL) \
                       SELECT host FROM h WHERE host IS NOT NULL";
            let mut statement = conn.prepare(sql)?;
            let rows = statement.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn outbox_heads(&self, peer_host: String, now: i64) -> StoreResult<Vec<(i64, String)>> {
        self.read(move |conn| {
            // Each group of the peer once, by the index, and its first row.
            let sql = "WITH RECURSIVE g(group_id) AS (\
                       SELECT MIN(group_id) FROM outbox WHERE peer_host = ?1 \
                       UNION ALL SELECT (SELECT MIN(group_id) FROM outbox \
                       WHERE peer_host = ?1 AND group_id > g.group_id) \
                       FROM g WHERE g.group_id IS NOT NULL) \
                       SELECT o.id, o.group_id FROM g JOIN outbox o ON o.id = \
                       (SELECT MIN(id) FROM outbox WHERE peer_host = ?1 AND group_id = g.group_id) \
                       WHERE o.next_at <= ?2 ORDER BY o.id";
            let mut statement = conn.prepare(sql)?;
            let rows = statement.query_map(params![peer_host, now], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn outbox_rows(&self, ids: Vec<i64>) -> StoreResult<Vec<OutboxRow>> {
        self.read(move |conn| {
            let sql = "SELECT id, peer_host, group_id, key, body, attempts FROM outbox \
                       WHERE id = ?1";
            let mut statement = conn.prepare(sql)?;
            let mut rows = Vec::with_capacity(ids.len());
            for id in ids {
                let row = statement.query_row([id], |row| {
                    Ok(OutboxRow {
                        id: row.get(0)?,
                        peer_host: row.get(1)?,
                        group_id: row.get(2)?,
                        key: row.get(3)?,
                        body: row.get(4)?,
                        attempts: row.get(5)?,
                    })
                });
                rows.extend(row.optional()?);
            }
            Ok(rows)
        })
        .await
    }

    async fn outbox_done(&self, id: i64) -> StoreResult<()> {
        self.write(move |tx| {
            delete_rows_tx(tx, "id = ?1", [id])?;
            Ok(())
        })
        .await
    }

    async fn outbox_retry(
        &self,
        id: i64,
        attempts: u32,
        next_at: i64,
        refused_at: Option<i64>,
    ) -> StoreResult<Option<i64>> {
        self.write(move |tx| {
            let sql = "UPDATE outbox SET attempts = ?2, next_at = ?3, refused_since = \
                       CASE WHEN ?4 IS NULL THEN NULL ELSE COALESCE(refused_since, ?4) END \
                       WHERE id = ?1 RETURNING refused_since";
            let row = tx.query_row(sql, params![id, attempts, next_at, refused_at], |row| {
                row.get::<_, Option<i64>>(0)
            });
            Ok(row.optional()?.flatten())
        })
        .await
    }

    async fn outbox_expire(&self, before: i64) -> StoreResult<u64> {
        // A membership notice waits: dropping it would leave the peer's
        // cell holding a removed member live (C11).
        self.write(move |tx| {
            let condition = "enqueued_at < ?1 AND message <> ?2";
            delete_rows_tx(tx, condition, params![before, super::NOTICE])
        })
        .await
    }

    async fn outbox_oldest(&self) -> StoreResult<Option<i64>> {
        self.read(|conn| {
            let sql = "SELECT MIN(enqueued_at) FROM outbox";
            Ok(conn.query_row(sql, [], |row| row.get(0))?)
        })
        .await
    }

    async fn members_reported(
        &self,
        group_id: String,
        from_host: String,
        members: Vec<(String, String)>,
        welcomed: Vec<String>,
        now: i64,
    ) -> StoreResult<()> {
        self.write(move |tx| {
            // A peer speaks for its own devices only.
            let homed = |device_id: &str| {
                device_id
                    .parse::<DeviceId>()
                    .is_ok_and(|device| device.address().host().eq_ignore_ascii_case(&from_host))
            };
            let sql = "UPDATE group_members SET device_id = ?3 \
                       WHERE group_id = ?1 AND member_ref = ?2 AND cell_host = ?4";
            let mut update = tx.prepare(sql)?;
            for (reference, device_id) in members.iter().filter(|(_, id)| homed(id)) {
                update.execute(params![group_id, reference, device_id, from_host])?;
            }
            // A welcome reference its cell did not answer for reached no
            // device there: it is no member.
            let sql = "UPDATE group_members SET left_at = COALESCE(left_at, ?3) \
                       WHERE group_id = ?1 AND member_ref = ?2 AND cell_host = ?4";
            let mut left = tx.prepare(sql)?;
            let named = |reference: &String| members.iter().any(|(known, _)| known == reference);
            for reference in welcomed.iter().filter(|reference| !named(reference)) {
                left.execute(params![group_id, reference, now, from_host])?;
            }
            Ok(())
        })
        .await
    }

    async fn handed_refs(&self, group_id: String, device_id: String) -> StoreResult<Vec<String>> {
        self.read(move |conn| {
            let sql = "SELECT h.member_ref FROM handed_members h \
                       JOIN mailboxes m ON m.mailbox_id = h.mailbox_id \
                       WHERE h.group_id = ?1 AND m.device_id = ?2 ORDER BY h.member_ref";
            let mut statement = conn.prepare(sql)?;
            let rows = statement.query_map([group_id, device_id], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn handed_devices(
        &self,
        group_id: String,
        refs: Vec<String>,
    ) -> StoreResult<Vec<(String, String)>> {
        self.read(move |conn| {
            let sql = "SELECT m.device_id FROM handed_members h \
                       JOIN mailboxes m ON m.mailbox_id = h.mailbox_id \
                       WHERE h.group_id = ?1 AND h.member_ref = ?2";
            let mut statement = conn.prepare(sql)?;
            let mut found = Vec::new();
            for reference in refs {
                let device = statement.query_row([&group_id, &reference], |row| row.get(0));
                if let Some(device_id) = device.optional()? {
                    found.push((reference, device_id));
                }
            }
            Ok(found)
        })
        .await
    }

    async fn handoff_apply(
        &self,
        from_host: String,
        key: String,
        handoff: Applied,
        now: i64,
    ) -> StoreResult<Option<(Vec<i64>, u64, Vec<(String, String)>)>> {
        apply::handoff_apply(self, from_host, key, handoff, now).await
    }
}

impl SqliteStore {
    /// What nothing could ever deliver, for a host no longer in `keep`
    /// (C10): deletes its outbox rows, and answers each such host with how
    /// many went; and marks its members of groups homed here left at
    /// `now`, so no row is written for them again and the groups can end.
    /// It blocks, and is called once, at start.
    pub fn outbox_set_aside(&self, keep: &[&str], now: i64) -> StoreResult<Vec<(String, u64)>> {
        let mut conn = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let tx = conn.transaction()?;
        let kept = |host: &String| keep.iter().any(|kept| kept.eq_ignore_ascii_case(host));
        let hosts: Vec<(String, i64)> = {
            let sql = "SELECT peer_host, COUNT(*) FROM outbox GROUP BY peer_host";
            let mut statement = tx.prepare(sql)?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let gone: Vec<(String, u64)> = hosts
            .into_iter()
            .filter(|(host, _)| !kept(host))
            .map(|(host, rows)| (host, u64::try_from(rows).unwrap_or(0)))
            .collect();
        for (host, _) in &gone {
            delete_rows_tx(&tx, "peer_host = ?1", [host])?;
        }
        let members: Vec<String> = {
            let sql = "SELECT DISTINCT cell_host FROM group_members \
                       WHERE cell_host IS NOT NULL AND left_at IS NULL";
            let mut statement = tx.prepare(sql)?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let sql = "UPDATE group_members SET left_at = ?2 \
                   WHERE cell_host = ?1 AND left_at IS NULL";
        for host in members.iter().filter(|host| !kept(host)) {
            tx.execute(sql, params![host, now])?;
        }
        tx.commit()?;
        Ok(gone)
    }
}
