//! The account's private MLS binding and its internal outbox target (docs/guidelines/
//! envelopes.md E2; docs/guidelines/delivery.md D15).

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::StoreError;

pub(crate) struct Creation {
    pub key: String,
    pub member_ref: String,
    pub delivery_token_hash: String,
}

pub(crate) enum Bootstrap {
    Missing,
    Pending(Creation),
    Provisioned,
}

pub(crate) fn bootstrap(conn: &Connection) -> Result<Bootstrap, StoreError> {
    Ok(conn
        .query_row(
            "SELECT group_id IS NOT NULL, creation_key, member_ref, delivery_token_hash
             FROM own_group WHERE singleton = 1",
            [],
            |row| {
                if row.get(0)? {
                    return Ok(Bootstrap::Provisioned);
                }
                Ok(Bootstrap::Pending(Creation {
                    key: row.get(1)?,
                    member_ref: row.get(2)?,
                    delivery_token_hash: row.get(3)?,
                }))
            },
        )
        .optional()?
        .unwrap_or(Bootstrap::Missing))
}

pub(crate) fn insert(
    tx: &Transaction<'_>,
    creation: &Creation,
    mls_group_id: &[u8],
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO own_group (singleton, creation_key, member_ref, delivery_token_hash, mls_group_id)
         VALUES (1, ?1, ?2, ?3, ?4)",
        params![creation.key, creation.member_ref, creation.delivery_token_hash, mls_group_id],
    )?;
    Ok(())
}

pub(crate) fn provision(
    tx: &Transaction<'_>,
    creation_key: &str,
    group_id: &str,
) -> Result<(), StoreError> {
    let changed = tx.execute(
        "UPDATE own_group SET group_id = ?1
         WHERE singleton = 1 AND creation_key = ?2 AND group_id IS NULL",
        params![group_id, creation_key],
    )?;
    if changed != 1 {
        return Err(StoreError::Db);
    }
    Ok(())
}

pub(crate) fn delivery_id(conn: &Connection) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT group_id FROM own_group WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

pub(crate) fn is_delivery(conn: &Connection, group_id: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM own_group WHERE singleton = 1 AND group_id = ?1)",
        )?
        .query_row([group_id], |row| row.get(0))?)
}

/// Only locally known delivery ids can be own-group Welcomes. The binding
/// may not yet have an MLS id on the device receiving its first Welcome.
pub(crate) fn approved(
    conn: &Connection,
    group_id: &str,
) -> Result<Option<Option<Vec<u8>>>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT mls_group_id FROM own_group WHERE singleton = 1 AND group_id = ?1")?
        .query_row([group_id], |row| row.get(0))
        .optional()?)
}

pub(crate) fn attach(
    conn: &Connection,
    group_id: &str,
    mls_group_id: &[u8],
) -> Result<(), StoreError> {
    let changed = conn.execute(
        "UPDATE own_group SET mls_group_id = ?2
         WHERE singleton = 1 AND group_id = ?1 AND (mls_group_id IS NULL OR mls_group_id = ?2)",
        params![group_id, mls_group_id],
    )?;
    if changed != 1 {
        return Err(StoreError::Db);
    }
    Ok(())
}

/// Project the established binding only. Repeated bootstrap must not
/// change posting rights or revive a removed target.
pub(crate) fn project(conn: &Connection, now_ms: u64) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO chats (id, group_id, mls_group_id, created_at, updated_at, kind, can_post)
         SELECT group_id, group_id, mls_group_id, ?1, ?1, 'own', 0 FROM own_group
         WHERE singleton = 1 AND group_id IS NOT NULL AND mls_group_id IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM chats WHERE id = own_group.group_id AND kind = 'own'
                   AND mls_group_id = own_group.mls_group_id
           )",
        [now_ms as i64],
    )?;
    Ok(())
}

/// Preserve application order and keys, but start the delivery budget at
/// admission, not at the time the private update was authored.
pub(crate) fn attach_pending(conn: &Connection, chat_id: &str) -> Result<bool, StoreError> {
    let moved = conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, plaintext, created_at)
         SELECT key, ?1, 'message', plaintext, ?2 FROM own_pending ORDER BY seq",
        params![chat_id, crate::clock::unix_seconds() as i64],
    )?;
    if moved != 0 {
        conn.execute("DELETE FROM own_pending", [])?;
    }
    Ok(moved != 0)
}

pub(crate) fn has_seed(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM own_seed WHERE chat_id = ?1)",
        [id],
        |row| row.get(0),
    )?)
}

/// Keep the application bytes, not an old MLS token or transport key, when
/// this device leaves. A later authenticated Welcome is the only release.
pub(crate) fn park_pending(conn: &Connection, chat_id: &str) -> Result<(), StoreError> {
    let mut select = conn.prepare_cached(
        "SELECT plaintext FROM outbox WHERE chat_id = ?1 AND kind = 'message'
         AND failed = 0 AND message_id IS NULL AND plaintext IS NOT NULL ORDER BY seq",
    )?;
    let mut rows = select.query([chat_id])?;
    let mut insert =
        conn.prepare_cached("INSERT INTO own_pending (key, plaintext) VALUES (?1, ?2)")?;
    while let Some(row) = rows.next()? {
        let bytes = row.get_ref(0)?.as_blob().map_err(|_| StoreError::Db)?;
        insert.execute(params![crate::codec::new_id(), bytes])?;
    }
    conn.execute(
        "DELETE FROM outbox WHERE chat_id = ?1 AND kind = 'message'
         AND failed = 0 AND message_id IS NULL AND plaintext IS NOT NULL",
        [chat_id],
    )?;
    Ok(())
}
