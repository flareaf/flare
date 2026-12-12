//! Push targets (docs/guidelines/push.md P3, P4): one row per device, where
//! its wakes go and when it was last woken. A target is kept as the device
//! gave it, because a wake is sent to it, and goes when the device
//! unregisters, is removed (`accounts::remove_device_tx`) or its provider
//! reports it dead. Nothing here is logged, and no row leaves the cell.

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};

use super::{SqliteStore, StoreResult, invalid};

/// Who carries a device's wakes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Apns,
    Fcm,
    UnifiedPush,
}

impl Provider {
    /// The column's text.
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Apns => "apns",
            Provider::Fcm => "fcm",
            Provider::UnifiedPush => "unifiedpush",
        }
    }

    fn parse(text: &str) -> Option<Provider> {
        match text {
            "apns" => Some(Provider::Apns),
            "fcm" => Some(Provider::Fcm),
            "unifiedpush" => Some(Provider::UnifiedPush),
            _ => None,
        }
    }
}

/// A device to wake now. It has no `Debug`: the target is never logged
/// (P4).
#[derive(Clone)]
pub struct PushTarget {
    pub device_id: String,
    pub provider: Provider,
    pub target: String,
}

/// What a claim of a wake found.
pub enum Claim {
    /// The window was open: the wake is this caller's to send.
    Send(PushTarget),
    /// The device was woken inside the window; `wait` seconds are left.
    Debounced { device_id: String, wait: i64 },
    /// The mailbox's device has no target.
    NoTarget,
}

#[async_trait]
pub trait PushStore: Send + Sync {
    /// Sets where `device_id`'s wakes go, replacing what was there, and
    /// forgets when it was last woken.
    async fn push_set(
        &self,
        device_id: String,
        provider: Provider,
        target: String,
    ) -> StoreResult<()>;

    /// Forgets `device_id`'s target, if it has one.
    async fn push_delete(&self, device_id: String) -> StoreResult<()>;

    /// Forgets `device_id`'s target if it is still `target`: a dead answer
    /// for the target a wake used leaves one registered since (P3).
    async fn push_delete_if(&self, device_id: String, target: String) -> StoreResult<()>;

    /// A read: the mailbox's device and when it was last woken, `None`
    /// when it has no target.
    async fn push_target(&self, mailbox_id: i64) -> StoreResult<Option<(String, Option<i64>)>>;

    /// Takes the wake of `mailbox_id`'s device at `now` if it was not woken
    /// in the last `window` seconds, in one statement, so two arrivals
    /// cannot both send.
    async fn push_claim_wake(&self, mailbox_id: i64, now: i64, window: i64) -> StoreResult<Claim>;

    /// Takes the wake of `device_id` at `now` whatever the window says:
    /// the deferred wake at the window's end.
    async fn push_force_wake(&self, device_id: String, now: i64)
    -> StoreResult<Option<PushTarget>>;
}

fn target_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn target(found: Option<(String, String, String)>) -> StoreResult<Option<PushTarget>> {
    let Some((device_id, provider, target)) = found else {
        return Ok(None);
    };
    let provider = Provider::parse(&provider).ok_or_else(invalid)?;
    Ok(Some(PushTarget {
        device_id,
        provider,
        target,
    }))
}

fn last_wake(conn: &Connection, mailbox_id: i64) -> StoreResult<Option<(String, Option<i64>)>> {
    let sql = "SELECT p.device_id, p.last_wake_at FROM push_targets p \
               JOIN mailboxes m ON m.device_id = p.device_id WHERE m.mailbox_id = ?1";
    let found = conn.query_row(sql, [mailbox_id], |row| Ok((row.get(0)?, row.get(1)?)));
    Ok(found.optional()?)
}

#[async_trait]
impl PushStore for SqliteStore {
    async fn push_set(
        &self,
        device_id: String,
        provider: Provider,
        target: String,
    ) -> StoreResult<()> {
        self.write(move |tx| {
            let sql = "INSERT INTO push_targets (device_id, provider, target, last_wake_at) \
                       VALUES (?1, ?2, ?3, NULL) ON CONFLICT (device_id) DO UPDATE SET \
                       provider = excluded.provider, target = excluded.target, last_wake_at = NULL";
            tx.execute(sql, params![device_id, provider.as_str(), target])?;
            Ok(())
        })
        .await
    }

    async fn push_delete(&self, device_id: String) -> StoreResult<()> {
        self.write(move |tx| {
            tx.execute("DELETE FROM push_targets WHERE device_id = ?1", [device_id])?;
            Ok(())
        })
        .await
    }

    async fn push_delete_if(&self, device_id: String, target: String) -> StoreResult<()> {
        self.write(move |tx| {
            let sql = "DELETE FROM push_targets WHERE device_id = ?1 AND target = ?2";
            tx.execute(sql, params![device_id, target])?;
            Ok(())
        })
        .await
    }

    async fn push_target(&self, mailbox_id: i64) -> StoreResult<Option<(String, Option<i64>)>> {
        self.read(move |conn| last_wake(conn, mailbox_id)).await
    }

    async fn push_claim_wake(&self, mailbox_id: i64, now: i64, window: i64) -> StoreResult<Claim> {
        self.write(move |tx| {
            let sql = "UPDATE push_targets SET last_wake_at = ?2 \
                       WHERE device_id = (SELECT device_id FROM mailboxes WHERE mailbox_id = ?1) \
                       AND (last_wake_at IS NULL OR last_wake_at <= ?2 - ?3) \
                       RETURNING device_id, provider, target";
            let claimed = tx
                .query_row(sql, params![mailbox_id, now, window], target_row)
                .optional()?;
            if let Some(claimed) = target(claimed)? {
                return Ok(Claim::Send(claimed));
            }
            Ok(match last_wake(tx, mailbox_id)? {
                None => Claim::NoTarget,
                Some((device_id, last)) => Claim::Debounced {
                    device_id,
                    wait: (last.unwrap_or(now) + window - now).max(0),
                },
            })
        })
        .await
    }

    async fn push_force_wake(
        &self,
        device_id: String,
        now: i64,
    ) -> StoreResult<Option<PushTarget>> {
        self.write(move |tx| {
            let sql = "UPDATE push_targets SET last_wake_at = ?2 WHERE device_id = ?1 \
                       RETURNING device_id, provider, target";
            let claimed = tx
                .query_row(sql, params![device_id, now], target_row)
                .optional()?;
            target(claimed)
        })
        .await
    }
}
