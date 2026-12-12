//! Device push intent in SQLCipher only (docs/guidelines/envelopes.md E2;
//! docs/guidelines/push.md P4).

use rusqlite::{Connection, OptionalExtension, params};

use super::StoreError;
use crate::push::PushProvider;

pub(super) const MIGRATION: &str = "
CREATE TABLE push_target (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    provider TEXT CHECK (provider IN ('apns', 'fcm', 'unifiedpush')),
    target TEXT,
    device TEXT,
    accepted INTEGER NOT NULL DEFAULT 0,
    removing INTEGER NOT NULL DEFAULT 0,
    retry_at INTEGER,
    CHECK ((provider IS NULL) = (target IS NULL))
);
";

pub(crate) struct Target {
    pub token: Option<(PushProvider, String)>,
    pub device: Option<String>,
    pub accepted: bool,
    pub removing: bool,
    pub retry_at: Option<i64>,
}

/// A reconnect with no pending mutation needs neither a turn nor a task.
pub(crate) fn due(conn: &Connection, device: Option<&str>, now: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM push_target WHERE
            (removing OR (target IS NOT NULL AND (NOT accepted OR device IS NOT ?1)))
            AND (retry_at IS NULL OR retry_at <= ?2 OR device IS NOT ?1))",
        params![device, now],
        |row| row.get(0),
    )?)
}

pub(crate) fn get(conn: &Connection) -> Result<Option<Target>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT provider, target, device, accepted, removing, retry_at
             FROM push_target WHERE id = 1",
            [],
            |row| {
                let provider: Option<String> = row.get(0)?;
                let provider = match provider.as_deref() {
                    Some("apns") => Some(PushProvider::Apns),
                    Some("fcm") => Some(PushProvider::Fcm),
                    Some("unifiedpush") => Some(PushProvider::Unifiedpush),
                    None => None,
                    Some(_) => return Err(rusqlite::Error::InvalidQuery),
                };
                Ok(Target {
                    token: provider.zip(row.get(1)?),
                    device: row.get(2)?,
                    accepted: row.get(3)?,
                    removing: row.get(4)?,
                    retry_at: row.get(5)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn put(
    conn: &Connection,
    provider: PushProvider,
    target: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO push_target (id, provider, target) VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET provider = excluded.provider,
             target = excluded.target, accepted = 0, removing = 0",
        params![provider.as_str(), target],
    )?;
    Ok(())
}

pub(crate) fn bind(conn: &Connection, device: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE push_target SET device = ?1, accepted = 0, retry_at = NULL WHERE id = 1",
        [device],
    )?;
    Ok(())
}

pub(crate) fn accepted(conn: &Connection) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE push_target SET accepted = 1, retry_at = NULL WHERE id = 1",
        [],
    )?;
    Ok(())
}

pub(crate) fn forget_token(conn: &Connection) -> Result<(), StoreError> {
    // An older successful or unconfirmed PUT may still exist on the cell.
    conn.execute(
        "UPDATE push_target SET provider = NULL, target = NULL WHERE id = 1",
        [],
    )?;
    Ok(())
}

pub(crate) fn removing(conn: &Connection) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE push_target SET removing = 1, accepted = 0, retry_at = NULL
         WHERE id = 1 AND removing = 0",
        [],
    )?;
    Ok(())
}

pub(crate) fn wait_until(conn: &Connection, at: i64) -> Result<(), StoreError> {
    conn.execute("UPDATE push_target SET retry_at = ?1 WHERE id = 1", [at])?;
    Ok(())
}

pub(crate) fn delete(conn: &Connection) -> Result<(), StoreError> {
    conn.execute("DELETE FROM push_target WHERE id = 1", [])?;
    Ok(())
}
