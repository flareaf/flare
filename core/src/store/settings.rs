//! Versioned shared settings and their original writer proofs in SQLCipher
//! (E2, E4; ARCHITECTURE.md D5). Admission forwards the winning version.

use rusqlite::{Connection, OptionalExtension, params};

use super::StoreError;
use crate::content::SyncSetting;

pub(crate) fn get(conn: &Connection, key: &str) -> Result<Option<(String, i64)>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT value, at FROM settings WHERE key = ?1")?
        .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?)
}

pub(crate) fn put(
    conn: &Connection,
    key: &str,
    setting: &SyncSetting,
    writer: &[u8; 32],
) -> Result<bool, StoreError> {
    let at = i64::try_from(setting.at).map_err(|_| StoreError::Db)?;
    Ok(conn.execute(
        "INSERT INTO settings(key, value, at, writer, credential, signature) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, at = excluded.at, writer = excluded.writer,
           credential = excluded.credential, signature = excluded.signature
         WHERE (excluded.at, excluded.writer) > (settings.at, settings.writer)",
        params![key, setting.value, at, writer, setting.credential, setting.signature],
    )? != 0)
}

/// Replaces this device's own version regardless of order: only for a
/// version it dated implausibly far ahead, which its siblings refused.
pub(crate) fn replace(
    conn: &Connection,
    key: &str,
    setting: &SyncSetting,
    writer: &[u8; 32],
) -> Result<bool, StoreError> {
    let at = i64::try_from(setting.at).map_err(|_| StoreError::Db)?;
    Ok(conn.execute(
        "INSERT INTO settings(key, value, at, writer, credential, signature) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, at = excluded.at, writer = excluded.writer,
           credential = excluded.credential, signature = excluded.signature",
        params![key, setting.value, at, writer, setting.credential, setting.signature],
    )? != 0)
}

pub(crate) fn page(
    conn: &Connection,
    after: &str,
    limit: usize,
) -> Result<Vec<(String, SyncSetting)>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT key, value, at, credential, signature FROM settings WHERE key > ?1 ORDER BY key LIMIT ?2"
    )?;
    let rows = statement.query_map(params![after, limit as i64], |row| {
        Ok((
            row.get(0)?,
            SyncSetting {
                value: row.get(1)?,
                at: row.get::<_, i64>(2)? as u64,
                credential: row.get(3)?,
                signature: row.get(4)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_clock_writes_converge_in_either_arrival_order() -> Result<(), StoreError> {
        for updates in [
            [([1; 32], "one"), ([2; 32], "two")],
            [([2; 32], "two"), ([1; 32], "one")],
        ] {
            let mut conn = Connection::open_in_memory()?;
            crate::store::schema::migrate(&mut conn)?;
            for (writer, value) in updates {
                let setting = SyncSetting {
                    value: value.into(),
                    at: 42,
                    credential: String::new(),
                    signature: String::new(),
                };
                put(&conn, "read_receipts", &setting, &writer)?;
            }
            assert_eq!(get(&conn, "read_receipts")?, Some(("two".into(), 42)));
        }
        Ok(())
    }
}
