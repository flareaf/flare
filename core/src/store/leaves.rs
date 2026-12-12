//! Exact MLS leaf activity and the own devices taken out of groups
//! (ARCHITECTURE.md D5, §8; docs/guidelines/envelopes.md E2, E4).

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::StoreError;

pub(super) const MIGRATION: &str = "ALTER TABLE account ADD COLUMN access_lost_at INTEGER;
    ALTER TABLE outbox ADD COLUMN removal_posted INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE own_group ADD COLUMN admission_verified INTEGER NOT NULL DEFAULT 1;
    CREATE TABLE leaf_commits (
        chat_id TEXT NOT NULL REFERENCES chats (id) ON DELETE CASCADE,
        leaf_key BLOB NOT NULL,
        at INTEGER NOT NULL,
        PRIMARY KEY (chat_id, leaf_key)
    );
    CREATE TABLE pending_device_removals (
        device_id TEXT PRIMARY KEY,
        leaf_key BLOB NOT NULL,
        access_revoked INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX pending_device_removals_pending ON pending_device_removals (device_id)
        WHERE access_revoked = 0;
    CREATE INDEX pending_device_removals_revoked ON pending_device_removals (leaf_key)
        WHERE access_revoked = 1;
    CREATE TABLE quiet_devices (
        leaf_key BLOB PRIMARY KEY,
        reason TEXT NOT NULL CHECK (reason IN ('quiet', 'removed')),
        at INTEGER NOT NULL
    );";

/// Record accepted activity in the same transaction as the MLS change.
pub(crate) fn touch(
    conn: &Connection,
    chat_id: &str,
    leaf_key: &[u8; 32],
    at: u64,
) -> Result<(), StoreError> {
    let at = i64::try_from(at).map_err(|_| StoreError::Db)?;
    conn.execute(
        "INSERT INTO leaf_commits (chat_id, leaf_key, at) VALUES (?1, ?2, ?3)
         ON CONFLICT (chat_id, leaf_key) DO UPDATE SET at = excluded.at
         WHERE excluded.at > leaf_commits.at",
        params![chat_id, leaf_key, at],
    )?;
    Ok(())
}

/// Missing evidence starts the quiet period now, never at the Unix epoch.
/// An ordinary maintenance read does not move the recorded time forward.
pub(crate) fn seen_or_now(
    conn: &Connection,
    chat_id: &str,
    leaf_key: &[u8; 32],
    now: u64,
) -> Result<u64, StoreError> {
    let mut query =
        conn.prepare_cached("SELECT at FROM leaf_commits WHERE chat_id = ?1 AND leaf_key = ?2")?;
    let seen = |query: &mut rusqlite::Statement<'_>| {
        query.query_row(params![chat_id, leaf_key], |row| row.get::<_, i64>(0))
    };
    if let Some(at) = seen(&mut query).optional()? {
        return u64::try_from(at).map_err(|_| StoreError::Db);
    }
    let at = i64::try_from(now).map_err(|_| StoreError::Db)?;
    let inserted = conn.execute(
        "INSERT INTO leaf_commits (chat_id, leaf_key, at) VALUES (?1, ?2, ?3)
         ON CONFLICT (chat_id, leaf_key) DO NOTHING",
        params![chat_id, leaf_key, at],
    )?;
    if inserted != 0 {
        return Ok(now);
    }
    u64::try_from(seen(&mut query)?).map_err(|_| StoreError::Db)
}

pub(crate) fn forget(
    conn: &Connection,
    chat_id: &str,
    leaf_key: &[u8; 32],
) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM leaf_commits WHERE chat_id = ?1 AND leaf_key = ?2",
        params![chat_id, leaf_key],
    )?;
    Ok(())
}

/// Does this chat currently contribute evidence for a confirmed removal?
pub(crate) fn has_revoked_leaf(conn: &Connection, chat_id: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (
                SELECT 1 FROM pending_device_removals r JOIN leaf_commits l USING (leaf_key)
                WHERE r.access_revoked = 1 AND l.chat_id = ?1
            )",
        )?
        .query_row([chat_id], |row| row.get(0))?)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DeviceRemoval {
    pub(crate) device_id: String,
    pub(crate) leaf_key: [u8; 32],
    pub(crate) access_revoked: bool,
}

fn removal(row: &Row<'_>) -> rusqlite::Result<DeviceRemoval> {
    Ok(DeviceRemoval {
        device_id: row.get(0)?,
        leaf_key: row.get(1)?,
        access_revoked: row.get(2)?,
    })
}

pub(crate) fn removal_get(
    conn: &Connection,
    device_id: &str,
) -> Result<Option<DeviceRemoval>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT device_id, leaf_key, access_revoked FROM pending_device_removals
             WHERE device_id = ?1",
        )?
        .query_row([device_id], removal)
        .optional()?)
}

/// Save the verified id and subject before DELETE. Replaying the identical
/// pair returns its stored phase; another subject can never replace it.
pub(crate) fn removal_prepare(
    conn: &Connection,
    device_id: &str,
    leaf_key: &[u8; 32],
) -> Result<DeviceRemoval, StoreError> {
    conn.execute(
        "INSERT INTO pending_device_removals (device_id, leaf_key) VALUES (?1, ?2)
         ON CONFLICT (device_id) DO NOTHING",
        params![device_id, leaf_key],
    )?;
    removal_get(conn, device_id)?
        .filter(|stored| &stored.leaf_key == leaf_key)
        .ok_or(StoreError::Db)
}

/// Mark only the journal entry whose exact DELETE has been verified. Return
/// true on the first transition so the caller can queue intents atomically.
/// Finished entries remain as tombstones independently of chat lifetime.
pub(crate) fn removal_confirm(
    conn: &Connection,
    device_id: &str,
    leaf_key: &[u8; 32],
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE pending_device_removals SET access_revoked = 1
         WHERE device_id = ?1 AND leaf_key = ?2 AND access_revoked = 0",
        params![device_id, leaf_key],
    )? != 0)
}

/// Page only unconfirmed DELETEs, starting with an empty cursor.
pub(crate) fn removals_pending(
    conn: &Connection,
    after: &str,
    limit: usize,
) -> Result<Vec<DeviceRemoval>, StoreError> {
    let limit = i64::try_from(limit).map_err(|_| StoreError::Db)?;
    let mut query = conn.prepare_cached(
        "SELECT device_id, leaf_key, access_revoked FROM pending_device_removals
         WHERE access_revoked = 0 AND device_id > ?1 ORDER BY device_id LIMIT ?2",
    )?;
    let rows = query.query_map(params![after, limit], removal)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Record a removal observed in the ordered own group. `removed` requires
/// verified roster evidence; an ordinary quiet leaf must still be registered.
pub(crate) fn quiet_put(
    conn: &Connection,
    leaf_key: &[u8; 32],
    reason: &str,
    at: u64,
) -> Result<(), StoreError> {
    let at = i64::try_from(at).map_err(|_| StoreError::Db)?;
    conn.execute(
        "INSERT INTO quiet_devices (leaf_key, reason, at) VALUES (?1, ?2, ?3)
         ON CONFLICT (leaf_key) DO UPDATE SET reason = excluded.reason, at = excluded.at
         WHERE quiet_devices.reason = 'quiet'
           AND (excluded.reason = 'removed' OR excluded.at > quiet_devices.at)",
        params![leaf_key, reason, at],
    )?;
    Ok(())
}

/// Clear quiet evidence after ordered re-admission, never a revocation.
pub(crate) fn quiet_delete(conn: &Connection, leaf_key: &[u8; 32]) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "DELETE FROM quiet_devices WHERE leaf_key = ?1 AND reason = 'quiet'",
        params![leaf_key],
    )? != 0)
}

/// Leaf restrictions for maintenance and admission. Confirmed DELETEs
/// override any quiet evidence; pending DELETEs do not prove revocation.
/// This does not read or change the local account's own access condition.
pub(crate) fn quiet_all(conn: &Connection) -> Result<HashMap<[u8; 32], String>, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT q.leaf_key, q.reason FROM quiet_devices q
         WHERE NOT EXISTS (
             SELECT 1 FROM pending_device_removals r
             WHERE r.leaf_key = q.leaf_key AND r.access_revoked = 1
         )
         UNION ALL
         SELECT leaf_key, 'removed' FROM pending_device_removals WHERE access_revoked = 1",
    )?;
    let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn snapshot(conn: &Connection) -> Result<BTreeSet<[u8; 32]>, StoreError> {
    let mut select = conn.prepare_cached(
        "SELECT leaf_key FROM quiet_devices
         UNION SELECT leaf_key FROM pending_device_removals WHERE access_revoked = 1",
    )?;
    let keys = select.query_map([], |row| row.get(0))?;
    Ok(keys.collect::<Result<_, _>>()?)
}

pub(crate) fn snapshot_verified(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT admission_verified FROM own_group WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

pub(crate) fn set_snapshot_verified(conn: &Connection, verified: bool) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE own_group SET admission_verified = ?1 WHERE singleton = 1",
        [verified],
    )?;
    Ok(())
}

pub(crate) fn admission_blocked(conn: &Connection, leaf: &[u8; 32]) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM quiet_devices WHERE leaf_key = ?1)
            OR EXISTS (SELECT 1 FROM pending_device_removals WHERE leaf_key = ?1)",
        )?
        .query_row([leaf], |row| row.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Store, chats, schema};

    fn insert_chat(conn: &Connection, id: &str) -> Result<(), StoreError> {
        chats::insert(
            conn,
            &chats::NewChat {
                id,
                mls_group_id: id.as_bytes(),
                group_id: None,
                peer_identity: None,
                name_from_invite: None,
                kind: crate::outcome::ChatKind::Group,
            },
            1,
        )
    }

    #[test]
    fn first_sight_gives_each_leaf_its_own_quiet_period() -> Result<(), StoreError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON")?;
        schema::migrate(&mut conn)?;
        insert_chat(&conn, "a")?;
        insert_chat(&conn, "b")?;
        let leaf = [1; 32];
        let sibling = [2; 32];
        assert_eq!(seen_or_now(&conn, "a", &leaf, 100)?, 100);
        assert_eq!(seen_or_now(&conn, "a", &leaf, 110)?, 100);
        assert_eq!(seen_or_now(&conn, "a", &sibling, 110)?, 110);
        assert_eq!(seen_or_now(&conn, "b", &leaf, 120)?, 120);

        forget(&conn, "a", &leaf)?;
        assert_eq!(seen_or_now(&conn, "a", &leaf, 130)?, 130);
        assert_eq!(seen_or_now(&conn, "a", &sibling, 130)?, 110);
        conn.execute("DELETE FROM chats WHERE id = 'a'", [])?;
        insert_chat(&conn, "a")?;
        assert_eq!(seen_or_now(&conn, "a", &leaf, 140)?, 140);
        assert_eq!(seen_or_now(&conn, "b", &leaf, 140)?, 120);
        Ok(())
    }

    #[test]
    fn accepted_activity_advances_only_the_signing_leaf() -> Result<(), StoreError> {
        let mut conn = Connection::open_in_memory()?;
        schema::migrate(&mut conn)?;
        insert_chat(&conn, "a")?;
        let signer = [1; 32];
        let sibling = [2; 32];
        assert_eq!(seen_or_now(&conn, "a", &signer, 100)?, 100);
        assert_eq!(seen_or_now(&conn, "a", &sibling, 100)?, 100);
        for at in [120, 110, 120, 90] {
            touch(&conn, "a", &signer, at)?;
        }
        assert_eq!(seen_or_now(&conn, "a", &signer, 130)?, 120);
        assert_eq!(seen_or_now(&conn, "a", &sibling, 130)?, 100);
        Ok(())
    }

    #[test]
    fn exact_removal_survives_reopen_and_quiet_clear() -> Result<(), StoreError> {
        let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
        let path = dir.path().join("flare.db");
        let store_key = [9; 32];
        let leaf = [1; 32];
        let sibling = [2; 32];
        let device = "device@home.test";
        {
            let store = Store::open(&path, &store_key)?;
            let conn = store.conn();
            assert!(!removal_prepare(conn, device, &leaf)?.access_revoked);
            assert!(!quiet_all(conn)?.contains_key(&leaf));
        }
        {
            let store = Store::open(&path, &store_key)?;
            let conn = store.conn();
            let pending = DeviceRemoval {
                device_id: device.into(),
                leaf_key: leaf,
                access_revoked: false,
            };
            assert_eq!(removals_pending(conn, "", 1)?, [pending]);
            assert!(matches!(
                removal_prepare(conn, device, &sibling),
                Err(StoreError::Db)
            ));
            assert!(!removal_confirm(conn, device, &sibling)?);
            assert!(!removal_confirm(conn, "unknown@home.test", &leaf)?);
            quiet_put(conn, &leaf, "quiet", 100)?;
            assert_eq!(
                quiet_all(conn)?.get(&leaf).map(String::as_str),
                Some("quiet")
            );
            assert!(removal_confirm(conn, device, &leaf)?);
        }
        let store = Store::open(&path, &store_key)?;
        let conn = store.conn();
        assert!(removal_prepare(conn, device, &leaf)?.access_revoked);
        assert!(!removal_confirm(conn, device, &leaf)?);
        assert!(removals_pending(conn, "", 1)?.is_empty());
        assert_eq!(quiet_all(conn)?, HashMap::from([(leaf, "removed".into())]));
        quiet_put(conn, &sibling, "quiet", 150)?;
        quiet_delete(conn, &sibling)?;
        quiet_delete(conn, &leaf)?;
        assert_eq!(quiet_all(conn)?, HashMap::from([(leaf, "removed".into())]));

        quiet_put(conn, &sibling, "removed", 160)?;
        quiet_put(conn, &sibling, "quiet", 170)?;
        quiet_delete(conn, &sibling)?;
        assert_eq!(
            quiet_all(conn)?.get(&sibling).map(String::as_str),
            Some("removed")
        );
        Ok(())
    }
}
